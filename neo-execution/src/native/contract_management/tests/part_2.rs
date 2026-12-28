#![allow(unused_imports)]

use super::*;

use super::super::*;
use crate::contract_state::NefFile;
use crate::execution_context_state::ExecutionContextState;
use crate::manifest::contract_manifest::MAX_MANIFEST_LENGTH;
use crate::manifest::{
    ContractAbi, ContractGroup, ContractManifest, ContractMethodDescriptor,
    ContractParameterDefinition, ContractPermission, WildCardContainer,
};
use neo_cryptography::{ECC, ECCurve, ECDsa, ECPoint};
use neo_primitives::codec::BinaryWriter;
use neo_primitives::trigger_type::TriggerType;
use neo_primitives::{CallFlags, ContractParameterType, UInt160, Verifiable, WitnessScope};
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::Witness;
use neo_protocol::payloads::{signer::Signer, transaction::Transaction};
use neo_storage::StorageItem;
use neo_storage::persistence::providers::MemoryStore;
use neo_storage::persistence::{PersistenceDataCache, SeekDirection, Store, StoreCache};
use neo_vm::{BinarySerializer, OpCode, StackItem};
use std::sync::Arc;

#[test]
fn get_contract_hashes_excludes_destroyed_contract_in_same_snapshot() {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let cm_hash = ContractManagement::new().hash();

    let mut engine = make_engine(Arc::clone(&snapshot), Some(UInt160::zero()), 50_000_000_000);

    let nef = make_nef(vec![OpCode::RET.byte()]);
    let manifest = default_manifest();
    let manifest_payload = manifest_bytes(&manifest);

    let contract_bytes = engine
        .call_native_contract(
            cm_hash,
            "deploy",
            &[nef.to_bytes(), manifest_payload, Vec::new()],
        )
        .expect("deploy");
    let contract = contract_from_bytes(&contract_bytes);

    engine
        .load_script(vec![OpCode::RET.byte()], CallFlags::ALL, None)
        .expect("load script");
    engine
        .call_contract_dynamic(&contract.hash, "testMethod", CallFlags::ALL, Vec::new())
        .expect("call contract");
    for context in engine.invocation_stack() {
        let state_arc =
            context.get_state_with_factory::<ExecutionContextState, _>(ExecutionContextState::new);
        let mut state = state_arc.lock();
        state.call_flags = CallFlags::ALL;
    }
    let state = engine.current_execution_state().expect("execution state");
    state.lock().native_calling_script_hash = Some(contract.hash);
    engine.refresh_context_tracking().expect("refresh context");
    engine
        .call_native_contract(cm_hash, "destroy", &[])
        .expect("destroy");

    let result = engine
        .call_native_contract(cm_hash, "getContractHashes", &[])
        .expect("getContractHashes");
    let iterator_id = u32::from_le_bytes(result.as_slice().try_into().expect("iterator id length"));

    let mut hashes = Vec::new();
    while engine
        .iterator_next_internal(iterator_id)
        .expect("iterator next")
    {
        let item = engine
            .iterator_value_internal(iterator_id)
            .expect("iterator value");
        let StackItem::Struct(struct_item) = item else {
            panic!("expected struct item");
        };
        let items = struct_item.items();
        let value_bytes = items[1].as_bytes().expect("value bytes");
        hashes.push(UInt160::from_bytes(&value_bytes).expect("hash"));
    }

    assert!(
        hashes.is_empty(),
        "destroyed contracts must not appear in getContractHashes results"
    );
}

#[test]
fn update_counter_peek_matches_the_stored_record() {
    let snapshot = PersistenceDataCache::new(false);
    let mut contract = ContractState {
        id: 7,
        hash: UInt160::from_bytes(&[0x11; 20]).expect("hash"),
        nef: make_nef(vec![OpCode::RET.byte()]),
        manifest: default_manifest(),
        update_counter: 0,
    };
    add_contract_to_snapshot(&snapshot, &contract);

    // The contract metadata cache keys records on `(hash, update_counter)`, so
    // the cheap two-byte peek has to report the counter the record stores.
    assert_eq!(
        ContractManagement::get_contract_update_counter_from_snapshot(&snapshot, &contract.hash)
            .expect("peek"),
        Some(0)
    );

    // An upgrade rewrites the record under the same hash and bumps the counter,
    // which is exactly what re-keys the metadata cache.
    contract.update_counter = 1;
    let mut writer = BinaryWriter::new();
    contract
        .serialize(&mut writer)
        .expect("serialize upgraded contract");
    snapshot.update(
        StorageKey::new(
            ContractManagement::ID,
            ContractManagement::contract_storage_key(&contract.hash),
        ),
        StorageItem::from_bytes(writer.into_bytes()),
    );
    assert_eq!(
        ContractManagement::get_contract_update_counter_from_snapshot(&snapshot, &contract.hash)
            .expect("peek after upgrade"),
        Some(1)
    );

    // An unknown hash and a record too short to carry a counter both report
    // nothing, so the cache is skipped instead of being addressed with a guess.
    let missing = UInt160::from_bytes(&[0x22; 20]).expect("hash");
    assert_eq!(
        ContractManagement::get_contract_update_counter_from_snapshot(&snapshot, &missing)
            .expect("peek missing"),
        None
    );

    let truncated = UInt160::from_bytes(&[0x33; 20]).expect("hash");
    snapshot.add(
        StorageKey::new(
            ContractManagement::ID,
            ContractManagement::contract_storage_key(&truncated),
        ),
        StorageItem::from_bytes(vec![0u8; 5]),
    );
    assert_eq!(
        ContractManagement::get_contract_update_counter_from_snapshot(&snapshot, &truncated)
            .expect("peek truncated"),
        None
    );

    // Canonical BinarySerializer stack-value storage layout (Struct[id, update_counter, ...]).
    contract.update_counter = 42;
    let stack_value = contract.to_stack_value();
    let serialized = BinarySerializer::serialize_stack_value(
        &stack_value,
        &neo_vm::ExecutionEngineLimits::default(),
    )
    .expect("serialize stack value");
    snapshot.update(
        StorageKey::new(
            ContractManagement::ID,
            ContractManagement::contract_storage_key(&contract.hash),
        ),
        StorageItem::from_bytes(serialized),
    );
    assert_eq!(
        ContractManagement::get_contract_update_counter_from_snapshot(&snapshot, &contract.hash)
            .expect("peek stack value"),
        Some(42)
    );
}

#[test]
fn faulted_deploy_overlay_never_leaks_into_shared_contract_management() {
    let base = Arc::new(PersistenceDataCache::new(false));
    let overlay = Arc::new(base.clone_cache());
    let cm = ContractManagement::new();
    let cm_hash = cm.hash();

    let nef = make_nef(vec![OpCode::RET.byte()]);
    let manifest = default_manifest();
    let manifest_payload = manifest_bytes(&manifest);

    let mut tx_engine = make_engine(Arc::clone(&overlay), Some(UInt160::zero()), 50_000_000_000);
    let contract_bytes = tx_engine
        .call_native_contract(
            cm_hash,
            "deploy",
            &[nef.to_bytes(), manifest_payload, Vec::new()],
        )
        .expect("deploy in uncommitted overlay");
    let deployed = contract_from_bytes(&contract_bytes);
    assert_eq!(deployed.id, 1);

    // Drop uncommitted overlay (simulating tx FAULT rollback).
    drop(tx_engine);
    drop(overlay);

    assert!(
        !cm.has_method_from_snapshot(base.as_ref(), &deployed.hash, "test", 0)
            .expect("snapshot query"),
        "rolled-back deploy must not leak into subsequent hasMethod checks"
    );

    // Subsequent deploy on a clean snapshot reusing the same ContractManagement gets ID 1 again.
    let next_overlay = Arc::new(base.clone_cache());
    let mut next_engine = make_engine(next_overlay, Some(UInt160::zero()), 50_000_000_000);
    let second_bytes = next_engine
        .call_native_contract(
            cm_hash,
            "deploy",
            &[nef.to_bytes(), manifest_bytes(&manifest), Vec::new()],
        )
        .expect("re-deploy after rolled-back tx");
    let second = contract_from_bytes(&second_bytes);
    assert_eq!(second.id, 1);
}

#[test]
fn deploy_and_update_reject_trailing_nef_bytes_and_skip_wrong_arity_deploy() {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let cm = ContractManagement::new();
    let cm_hash = cm.hash();

    let mut nef_trailing = make_nef(vec![OpCode::RET.byte()]).to_bytes();
    nef_trailing.push(0x99);

    // C# `nefFile.AsSerializable<NefFile>()` ignores trailing bytes in deploy/update.
    // Wrong-arity `_deploy()` (0 args instead of 2) must be skipped cleanly on both deploy & update.
    let valid_nef = make_nef(vec![OpCode::RET.byte()]).to_bytes();
    let wrong_deploy_method = ContractMethodDescriptor::new(
        "_deploy".to_string(),
        Vec::new(),
        ContractParameterType::Void,
        0,
        false,
    )
    .expect("_deploy method");
    let mut wrong_manifest = default_manifest();
    wrong_manifest.abi = ContractAbi::new(vec![wrong_deploy_method], Vec::new());

    let mut engine = make_engine(Arc::clone(&snapshot), Some(UInt160::zero()), 50_000_000_000);
    let deployed_bytes = engine
        .call_native_contract(
            cm_hash,
            "deploy",
            &[
                nef_trailing.clone(),
                manifest_bytes(&wrong_manifest),
                Vec::new(),
            ],
        )
        .expect("deploy with trailing NEF bytes matches C# AsSerializable");
    let deployed = contract_from_bytes(&deployed_bytes);
    assert_eq!(deployed.nef.to_bytes(), valid_nef);

    let mut update_engine = make_engine(Arc::clone(&snapshot), None, 50_000_000_000);
    update_engine
        .load_script(
            vec![OpCode::RET.byte()],
            CallFlags::ALL,
            Some(deployed.hash),
        )
        .expect("load script");
    let state = update_engine
        .current_execution_state()
        .expect("execution state");
    {
        let mut state = state.lock();
        state.native_calling_script_hash = Some(deployed.hash);
    }
    update_engine
        .refresh_context_tracking()
        .expect("refresh context");

    update_engine
        .call_native_contract(
            cm_hash,
            "update",
            &[nef_trailing, manifest_bytes(&wrong_manifest), Vec::new()],
        )
        .expect("update with trailing NEF bytes matches C# AsSerializable");

    update_engine
        .call_native_contract(
            cm_hash,
            "update",
            &[valid_nef, manifest_bytes(&wrong_manifest), Vec::new()],
        )
        .expect("update should skip wrong-arity _deploy");
}

#[test]
fn inline_gas_on_nep17_payment_succeeds_during_block_account_and_destroy() {
    use neo_protocol::Hardfork;

    let mut settings = ProtocolSettings::testnet();
    for hf in [
        Hardfork::HfAspidochelone,
        Hardfork::HfBasilisk,
        Hardfork::HfCockatrice,
        Hardfork::HfDomovoi,
        Hardfork::HfEchidna,
        Hardfork::HfFaun,
        Hardfork::HfGorgon,
    ] {
        settings.hardforks.insert(hf, 0);
    }
    // Keep HfHuyao inactive so blockAccount & destroy invoke contract's onNEP17Payment.
    settings.hardforks.remove(&Hardfork::HfHuyao);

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
    persist.native_on_persist().expect("native on_persist");

    // Build a contract implementing safe/void `onNEP17Payment(Any, Integer, Any) -> RET` and `destroy()`.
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
    .expect("onNEP17Payment");
    let mut manifest = ContractManifest::new("Holder".to_string());
    manifest.abi = ContractAbi::new(vec![on_payment], Vec::new());
    let nef = make_nef(vec![
        OpCode::INITSLOT.byte(),
        0x00,
        0x03,
        OpCode::RET.byte(),
    ]);

    let sender = crate::native::NativeHelpers::get_bft_address(&settings.standby_validators());
    let mut deploy_tx = Transaction::new();
    deploy_tx.set_signers(vec![Signer::new(sender, WitnessScope::GLOBAL)]);
    let mut deploy_engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(Arc::new(deploy_tx)),
        Arc::clone(&snapshot),
        None,
        settings.clone(),
        50_000_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("deploy engine");
    deploy_engine
        .load_script(vec![OpCode::RET.byte()], CallFlags::ALL, None)
        .expect("load script");

    let cm = ContractManagement::new();
    let deployed_bytes = deploy_engine
        .call_native_contract(
            cm.hash(),
            "deploy",
            &[nef.to_bytes(), manifest_bytes(&manifest), Vec::new()],
        )
        .expect("deploy contract");
    let holder = contract_from_bytes(&deployed_bytes);

    // Give the contract NEO so unvoting/revoking inside blockAccount & destroy triggers GAS minting.
    let neo = crate::native::NeoToken::new();
    let gas = crate::native::GasToken::new();
    let empty_data =
        BinarySerializer::serialize(&StackItem::null(), deploy_engine.execution_limits())
            .expect("serialize null");
    deploy_engine
        .call_native_contract(
            neo.hash(),
            "transfer",
            &[
                sender.to_bytes(),
                holder.hash.to_bytes(),
                BigInt::from(1000).to_signed_bytes_le(),
                empty_data,
            ],
        )
        .expect("transfer neo to holder");
    deploy_engine
        .process_pending_native_calls()
        .expect("process transfer callback");
    assert_eq!(deploy_engine.execute_allow_fault(), neo_vm::VmState::HALT);

    // Advance block height so GAS accrued > 0 when blockAccount / destroy revokes NEO reward.
    let mut next_block = genesis;
    next_block.header.set_index(2);
    next_block
        .header
        .set_timestamp(next_block.header.timestamp() + 15_000);
    let mut committee_tx = Transaction::new();
    committee_tx.set_signers(vec![Signer::new(sender, WitnessScope::GLOBAL)]);
    let mut committee_engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(Arc::new(committee_tx)),
        Arc::clone(&snapshot),
        Some(next_block),
        settings,
        50_000_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("committee engine");
    committee_engine
        .load_script(vec![OpCode::RET.byte()], CallFlags::ALL, None)
        .expect("load script");

    // Destroying from the contract's own execution frame (Gorgon order: block_account -> erase -> destroy)
    // must mint unclaimed GAS with inline onNEP17Payment BEFORE erasing/blocking the contract!
    let mut holder_engine = committee_engine;
    let holder_arc = Arc::new(holder.clone());
    holder_engine
        .load_script_with_state(vec![OpCode::RET.byte()], -1, 0, move |state| {
            state.call_flags = CallFlags::ALL;
            state.script_hash = Some(holder_arc.hash);
            state.native_calling_script_hash = Some(holder_arc.hash);
            state.contract = Some(Arc::clone(&holder_arc));
        })
        .expect("load holder script");
    holder_engine
        .call_native_contract(cm.hash(), "destroy", &[])
        .expect("destroy on NEO-holding contract must run onNEP17Payment inline before erasing");
    let holder_snapshot = holder_engine.snapshot_cache();
    assert!(
        gas.balance_of_snapshot(holder_snapshot.as_ref(), &holder.hash)
            .expect("holder gas balance")
            > BigInt::from(0),
        "holder contract must have received accrued GAS before being blocked/destroyed"
    );
    assert!(
        ContractManagement::get_contract_from_snapshot(holder_snapshot.as_ref(), &holder.hash)
            .expect("snapshot read")
            .is_none(),
        "destroyed contract must be erased"
    );
}

#[test]
fn destroy_clears_contract_storage_with_cold_engine_cache() {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let cm = ContractManagement::new();

    let mut deploy_engine =
        make_engine(Arc::clone(&snapshot), Some(UInt160::zero()), 50_000_000_000);
    let nef = make_nef(vec![OpCode::RET.byte()]);
    let manifest = default_manifest();
    let contract_bytes = deploy_engine
        .call_native_contract(
            cm.hash(),
            "deploy",
            &[nef.to_bytes(), manifest_bytes(&manifest), Vec::new()],
        )
        .expect("deploy");
    let contract = contract_from_bytes(&contract_bytes);

    let storage_key = StorageKey::new(contract.id, vec![0x07, 0x08]);
    snapshot.add(storage_key, StorageItem::from_bytes(vec![0xaa, 0xbb]));

    // Start a brand-new engine with no warm `engine.contracts` or `cached_contract_metadata`.
    let mut cold_engine = make_engine(Arc::clone(&snapshot), Some(UInt160::zero()), 50_000_000_000);
    let contract_arc = Arc::new(contract.clone());
    cold_engine
        .load_script_with_state(vec![OpCode::RET.byte()], -1, 0, move |state| {
            state.call_flags = CallFlags::ALL;
            state.script_hash = Some(contract_arc.hash);
            state.native_calling_script_hash = Some(contract_arc.hash);
            state.contract = Some(Arc::clone(&contract_arc));
        })
        .expect("load cold contract context");
    cold_engine
        .call_native_contract(cm.hash(), "destroy", &[])
        .expect("destroy on cold engine must clear contract storage by contract.id");

    let engine_snapshot = cold_engine.snapshot_cache();
    let prefix = StorageKey::new(contract.id, Vec::new());
    assert!(
        engine_snapshot
            .find(Some(&prefix), SeekDirection::Forward)
            .next()
            .is_none(),
        "contract storage must be wiped even when engine contract caches are cold"
    );
}

#[test]
fn deploy_validates_abi_names_void_params_and_permission_methods_like_csharp() {
    let cm = ContractManagement::new();
    let nef = make_nef(vec![OpCode::RET.byte()]);
    let nef_bytes = nef.to_bytes();

    // 1. Valid manifest with `"methods": []` permission must succeed (matches live C# seed1.neo.org).
    let empty_perm_methods = serde_json::json!({
        "name": "PermEmpty",
        "groups": [],
        "features": {},
        "supportedstandards": [],
        "abi": {
            "methods": [{ "name": "m", "parameters": [], "returntype": "Void", "offset": 0, "safe": false }],
            "events": []
        },
        "permissions": [{ "contract": "*", "methods": [] }],
        "trusts": [],
        "extra": null
    });
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let mut ok_engine = make_engine(snapshot, Some(UInt160::zero()), 50_000_000_000);
    ok_engine
        .call_native_contract(
            cm.hash(),
            "deploy",
            &[
                nef_bytes.clone(),
                serde_json::to_vec(&empty_perm_methods).unwrap(),
                Vec::new(),
            ],
        )
        .expect("permissions with empty methods array must deploy like C#");

    // 2. Duplicate permission method, empty method/event/param names, Void params, and duplicate params must fail.
    let invalid_manifests = [
        serde_json::json!({
            "name": "DupPerm",
            "groups": [],
            "features": {},
            "supportedstandards": [],
            "abi": {
                "methods": [{ "name": "m", "parameters": [], "returntype": "Void", "offset": 0, "safe": false }],
                "events": []
            },
            "permissions": [{ "contract": "*", "methods": ["a", "a"] }],
            "trusts": [],
            "extra": null
        }),
        serde_json::json!({
            "name": "EmptyMethod",
            "groups": [],
            "features": {},
            "supportedstandards": [],
            "abi": {
                "methods": [{ "name": "", "parameters": [], "returntype": "Void", "offset": 0, "safe": false }],
                "events": []
            },
            "permissions": [{ "contract": "*", "methods": "*" }],
            "trusts": [],
            "extra": null
        }),
        serde_json::json!({
            "name": "VoidParam",
            "groups": [],
            "features": {},
            "supportedstandards": [],
            "abi": {
                "methods": [{ "name": "m", "parameters": [{ "name": "p", "type": "Void" }], "returntype": "Void", "offset": 0, "safe": false }],
                "events": []
            },
            "permissions": [{ "contract": "*", "methods": "*" }],
            "trusts": [],
            "extra": null
        }),
        serde_json::json!({
            "name": "DupParam",
            "groups": [],
            "features": {},
            "supportedstandards": [],
            "abi": {
                "methods": [{ "name": "m", "parameters": [{ "name": "p", "type": "Integer" }, { "name": "p", "type": "Integer" }], "returntype": "Void", "offset": 0, "safe": false }],
                "events": []
            },
            "permissions": [{ "contract": "*", "methods": "*" }],
            "trusts": [],
            "extra": null
        }),
        serde_json::json!({
            "name": "EmptyEvent",
            "groups": [],
            "features": {},
            "supportedstandards": [],
            "abi": {
                "methods": [{ "name": "m", "parameters": [], "returntype": "Void", "offset": 0, "safe": false }],
                "events": [{ "name": "", "parameters": [] }]
            },
            "permissions": [{ "contract": "*", "methods": "*" }],
            "trusts": [],
            "extra": null
        }),
    ];

    for bad in invalid_manifests {
        let snap = Arc::new(PersistenceDataCache::new(false));
        let mut engine = make_engine(snap, Some(UInt160::zero()), 50_000_000_000);
        assert!(
            engine
                .call_native_contract(
                    cm.hash(),
                    "deploy",
                    &[
                        nef_bytes.clone(),
                        serde_json::to_vec(&bad).unwrap(),
                        Vec::new()
                    ],
                )
                .is_err(),
            "invalid manifest must fail deploy: {bad}"
        );
    }
}

#[test]
fn destroy_unknown_contract_is_noop_and_deploy_charges_fee_before_parsing() {
    let cm = ContractManagement::new();
    let snap = Arc::new(PersistenceDataCache::new(false));
    let mut engine = make_engine(Arc::clone(&snap), Some(UInt160::zero()), 50_000_000_000);
    engine
        .load_script_with_state(vec![neo_vm::OpCode::RET.byte()], -1, 0, |state| {
            state.call_flags = CallFlags::ALL;
            state.native_calling_script_hash = Some(UInt160::from([0x77; 20]));
        })
        .expect("caller state");
    cm.destroy(&mut engine)
        .expect("destroy on missing contract must return Ok(())");

    // Deploy with malformed NEF + malformed manifest must still charge minimum deployment fee before failing parse.
    let min_fee = cm
        .get_minimum_deployment_fee_from_snapshot(snap.as_ref())
        .unwrap();
    let fee_before = engine.gas_consumed();
    let err = cm
        .deploy(&mut engine, vec![0xFF, 0x00, 0x01], vec![0x7B], Vec::new())
        .expect_err("malformed NEF must fail deploy");
    let _ = err;
    assert!(
        engine.gas_consumed().saturating_sub(fee_before) >= min_fee,
        "deploy must charge deployment fee before parsing NEF/manifest"
    );
}

#[test]
fn update_charges_storage_fee_before_contract_lookup_or_payload_checks() {
    let cm = ContractManagement::new();
    let snap = Arc::new(PersistenceDataCache::new(false));
    let mut engine = make_engine(Arc::clone(&snap), Some(UInt160::zero()), 50_000_000_000);
    engine
        .load_script_with_state(vec![neo_vm::OpCode::RET.byte()], -1, 0, |state| {
            state.call_flags = CallFlags::ALL;
            state.native_calling_script_hash = Some(UInt160::from([0x78; 20]));
        })
        .expect("caller state");

    let payload = vec![0xAA; 10];
    let expected_fee = i64::from(engine.storage_price()) * (payload.len() as i64);
    let fee_before = engine.gas_consumed();
    let err = cm
        .update(&mut engine, Some(payload), None, Vec::new())
        .expect_err("missing contract update must fail");
    let _ = err;
    assert!(
        engine.gas_consumed().saturating_sub(fee_before) >= expected_fee,
        "update must bill storage fee before contract existence check"
    );
}

#[test]
fn destroy_does_not_corrupt_byte_swapped_contract_id_entry() {
    use crate::ContractState;
    use crate::contract_state::NefFile;
    use crate::manifest::ContractManifest;
    use neo_primitives::WitnessScope;
    use neo_protocol::payloads::Signer;
    use neo_storage::{StorageItem, StorageKey};
    use neo_vm::Interoperable;

    let cm = ContractManagement::new();
    let snap = Arc::new(PersistenceDataCache::new(false));

    let hash_256 = UInt160::from([0x21; 20]);
    let hash_65536 = UInt160::from([0x22; 20]);
    let nef = NefFile::new("test".to_string(), vec![neo_vm::OpCode::RET.byte()]);
    let c256 = ContractState::new(
        256,
        hash_256,
        nef.clone(),
        ContractManifest::new("c256".to_string()),
    );
    let c65536 = ContractState::new(
        65_536,
        hash_65536,
        nef,
        ContractManifest::new("c65536".to_string()),
    );

    let persist_contract = |state: &ContractState| {
        snap.add(
            StorageKey::new(cm.id, ContractManagement::contract_storage_key(&state.hash)),
            StorageItem::from_bytes(
                neo_vm::BinarySerializer::serialize(
                    &state.to_stack_item().unwrap(),
                    &neo_vm::ExecutionEngineLimits::default(),
                )
                .unwrap(),
            ),
        );
        snap.add(
            StorageKey::new(cm.id, ContractManagement::contract_id_storage_key(state.id)),
            StorageItem::from_bytes(state.hash.as_bytes().to_vec()),
        );
    };
    persist_contract(&c256);
    persist_contract(&c65536);

    let settings = ProtocolSettings::default_settings();
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(Arc::new({
            let mut tx = neo_protocol::payloads::Transaction::new();
            tx.set_signers(vec![Signer::new(UInt160::zero(), WitnessScope::NONE)]);
            tx
        }) as Arc<dyn neo_primitives::Verifiable>),
        Arc::clone(&snap),
        None,
        settings,
        50_000_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("engine");
    engine
        .load_script_with_state(vec![neo_vm::OpCode::RET.byte()], -1, 0, |state| {
            state.call_flags = CallFlags::ALL;
            state.native_calling_script_hash = Some(hash_256);
        })
        .expect("caller state");
    engine.refresh_context_tracking().expect("refresh context");

    cm.destroy(&mut engine).expect("destroy id=256");

    // id=256 is removed, while id=65536 (0x00010000 == 256i32.to_le_bytes()) remains intact.
    let post_snap = engine.snapshot_cache();
    assert!(
        ContractManagement::get_contract_by_id_from_snapshot(post_snap.as_ref(), 256)
            .unwrap()
            .is_none()
    );
    let survived = ContractManagement::get_contract_by_id_from_snapshot(post_snap.as_ref(), 65_536)
        .unwrap()
        .expect("id=65536 must remain intact after destroying id=256");
    assert_eq!(survived.hash, hash_65536);
}

#[test]
fn test_get_large_contract_buf() {
    use neo_vm::{StackItem, stack_item::Buffer};
    let cm = ContractManagement::new();
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let hash = UInt160::from([0x33; 20]);
    let manifest = crate::manifest::ContractManifest {
        name: "Big".to_string(),
        extra: Some(serde_json::json!({ "pad": "x".repeat(12_000) })),
        ..Default::default()
    };
    let mut nef = NefFile {
        compiler: "test".to_string(),
        source: String::new(),
        tokens: Vec::new(),
        script: vec![0x40; 125_000],
        checksum: 0,
    };
    nef.update_checksum();
    let contract = ContractState {
        id: 7,
        update_counter: 0,
        hash,
        nef,
        manifest,
    };
    assert!(
        contract
            .serialize_binary_stack_value(&neo_vm::ExecutionEngineLimits::default())
            .is_err()
    );
    add_contract_to_snapshot(&snapshot, &contract);

    let mut engine = make_engine(snapshot, None, 10_000_000_000);
    let by_buf = cm
        .try_invoke_stack_items(
            &mut engine,
            "getContract",
            &[StackItem::Buffer(Buffer::new(hash.to_bytes().clone()))],
            true,
        )
        .expect("fast path handles Buffer")
        .expect("getContract ok");
    assert!(matches!(by_buf, StackItem::Array(_)));

    let by_bs = cm
        .try_invoke_stack_items(
            &mut engine,
            "getContractById",
            &[StackItem::from_byte_string(7i32.to_le_bytes().to_vec())],
            true,
        )
        .expect("fast path handles ByteString")
        .expect("getContractById ok");
    assert!(matches!(by_bs, StackItem::Array(_)));
}
