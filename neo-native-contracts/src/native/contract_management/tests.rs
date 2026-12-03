//!
//! tests.rs - Unit tests for ContractManagement
//!
//! Migrated from `neo-core/src/smart_contract/native/contract_management/tests.rs`.
//! Import roots move to their owning crates: `crate::neo_codec` → `neo_codec`,
//! `crate::neo_vm`/`crate::smart_contract::binary_serializer` → `neo_vm`,
//! `crate::network::p2p::payloads::*`/`crate::witness`/`crate::protocol_settings`
//! → `neo_protocol`, `crate::persistence::*` → `neo_storage`,
//! `crate::smart_contract::*` → `neo_smart_contract`/`neo_primitives`,
//! `crate::wallets::KeyPair` → `neo_cryptography` P-256 primitives (no neo-wallets
//! dev-dependency; breaks the native-contracts <-> wallets dev cycle),
//! `crate::{UInt160, Verifiable, WitnessScope}` → `neo_primitives`.
//!

use super::*;
use neo_cryptography::{ECC, ECCurve, ECDsa, ECPoint};
use neo_codec::BinaryWriter;
use neo_primitives::trigger_type::TriggerType;
use neo_primitives::{CallFlags, ContractParameterType, UInt160, Verifiable, WitnessScope};
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::Witness;
use neo_protocol::payloads::{signer::Signer, transaction::Transaction};
use neo_smart_contract::contract_state::NefFile;
use neo_smart_contract::execution_context_state::ExecutionContextState;
use neo_smart_contract::manifest::contract_manifest::MAX_MANIFEST_LENGTH;
use neo_smart_contract::manifest::{
    ContractAbi, ContractGroup, ContractManifest, ContractMethodDescriptor,
    ContractParameterDefinition, ContractPermission, WildCardContainer,
};
use neo_storage::StorageItem;
use neo_storage::persistence::providers::MemoryStore;
use neo_storage::persistence::{PersistenceDataCache, SeekDirection, Store, StoreCache};
use neo_vm::{BinarySerializer, OpCode, StackItem};
use std::sync::Arc;

fn default_manifest() -> ContractManifest {
    let method = ContractMethodDescriptor::new(
        "testMethod".to_string(),
        Vec::new(),
        ContractParameterType::Void,
        0,
        true,
    )
    .expect("method descriptor");
    let abi = ContractAbi::new(vec![method], Vec::new());

    ContractManifest {
        name: "testManifest".to_string(),
        groups: Vec::new(),
        features: Default::default(),
        supported_standards: Vec::new(),
        abi,
        permissions: vec![ContractPermission::default_wildcard()],
        trusts: WildCardContainer::create_wildcard(),
        extra: None,
    }
}

fn manifest_bytes(manifest: &ContractManifest) -> Vec<u8> {
    let json = manifest.to_json().expect("manifest json");
    serde_json::to_vec(&json).expect("manifest json bytes")
}

fn make_nef(script: Vec<u8>) -> NefFile {
    NefFile::new(String::new(), script)
}

fn contract_from_bytes(bytes: &[u8]) -> ContractState {
    let value =
        BinarySerializer::deserialize_stack_value(bytes).expect("deserialize contract state value");
    let mut contract = ContractState::default();
    contract
        .from_stack_value(value)
        .expect("parse contract state value");
    contract
}

fn assert_native_contract_error_contains(err: Error, expected: &str) {
    match err {
        Error::Execution { message } => {
            assert!(
                message.contains(expected),
                "expected native contract error containing `{expected}`, got `{message}`"
            );
        }
        other => panic!("expected native contract error containing `{expected}`, got {other:?}"),
    }
}

fn add_contract_to_snapshot(snapshot: &PersistenceDataCache, contract: &ContractState) {
    let mut writer = BinaryWriter::new();
    contract.serialize(&mut writer).expect("serialize contract");
    let key = StorageKey::new(
        ContractManagement::ID,
        ContractManagement::contract_storage_key(&contract.hash),
    );
    snapshot.add(key, StorageItem::from_bytes(writer.into_bytes()));

    let id_key = StorageKey::new(
        ContractManagement::ID,
        ContractManagement::contract_id_storage_key(contract.id),
    );
    snapshot.add(
        id_key,
        StorageItem::from_bytes(contract.hash.to_bytes().clone()),
    );
}

fn make_engine(
    snapshot: Arc<PersistenceDataCache>,
    sender: Option<UInt160>,
    gas_limit: i64,
) -> ApplicationEngine {
    let container = sender.map(|account| {
        let mut tx = Transaction::new();
        tx.set_signers(vec![Signer::new(account, WitnessScope::GLOBAL)]);
        tx.add_witness(Witness::new());
        Arc::new(tx) as Arc<dyn Verifiable>
    });

    let mut settings = ProtocolSettings::default();
    settings.hardforks.clear();
    ApplicationEngine::new(
        TriggerType::Application,
        container,
        snapshot,
        None,
        settings,
        gas_limit,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("engine")
}

#[test]
fn deploy_rejects_missing_sender_and_invalid_payloads() {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let cm_hash = ContractManagement::new().hash();
    let nef = make_nef(vec![OpCode::RET.byte(); u8::MAX as usize]);
    let nef_bytes = nef.to_bytes();
    let manifest = default_manifest();
    let manifest_payload = manifest_bytes(&manifest);

    let mut no_sender = make_engine(Arc::clone(&snapshot), None, 50_000_000_000);
    let err = no_sender
        .call_native_contract(
            cm_hash,
            "deploy",
            &[nef_bytes.clone(), manifest_payload.clone(), Vec::new()],
        )
        .expect_err("missing sender should fail");
    assert_native_contract_error_contains(err, "Deploy must be invoked by a transaction");

    let mut oversized_manifest =
        make_engine(Arc::clone(&snapshot), Some(UInt160::zero()), 50_000_000_000);
    let too_large = vec![0u8; MAX_MANIFEST_LENGTH + 1];
    let err = oversized_manifest
        .call_native_contract(
            cm_hash,
            "deploy",
            &[nef_bytes.clone(), too_large, Vec::new()],
        )
        .expect_err("oversized manifest should fail");
    assert_native_contract_error_contains(err, "Manifest exceeds maximum allowed length");

    let mut empty_nef = make_engine(Arc::clone(&snapshot), Some(UInt160::zero()), 50_000_000_000);
    let err = empty_nef
        .call_native_contract(
            cm_hash,
            "deploy",
            &[Vec::new(), manifest_payload.clone(), Vec::new()],
        )
        .expect_err("empty NEF should fail");
    assert_native_contract_error_contains(err, "NEF file length cannot be zero");

    let mut empty_manifest =
        make_engine(Arc::clone(&snapshot), Some(UInt160::zero()), 50_000_000_000);
    let err = empty_manifest
        .call_native_contract(
            cm_hash,
            "deploy",
            &[nef_bytes.clone(), Vec::new(), Vec::new()],
        )
        .expect_err("empty manifest should fail");
    assert_native_contract_error_contains(err, "Manifest length cannot be zero");

    let mut insufficient_gas =
        make_engine(Arc::clone(&snapshot), Some(UInt160::zero()), 10_000_000);
    let err = insufficient_gas
        .call_native_contract(
            cm_hash,
            "deploy",
            &[nef_bytes, manifest_payload, Vec::new()],
        )
        .expect_err("insufficient gas should fail");
    assert_native_contract_error_contains(err, "Insufficient gas");
}

#[test]
fn deploy_returns_expected_hash_and_prevents_duplicates() {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let cm_hash = ContractManagement::new().hash();
    let nef = make_nef(vec![OpCode::RET.byte(); u8::MAX as usize]);
    let nef_bytes = nef.to_bytes();
    let manifest = default_manifest();
    let manifest_payload = manifest_bytes(&manifest);

    let mut engine = make_engine(snapshot, Some(UInt160::zero()), 50_000_000_000);
    let expected_hash =
        UInt160::parse("0x7b37d4bd3d87f53825c3554bd1a617318235a685").expect("contract hash");
    let absent = engine
        .call_native_contract(cm_hash, "getContract", &[expected_hash.to_bytes()])
        .expect("cache absent contract");
    assert!(absent.is_empty());
    let contract_bytes = engine
        .call_native_contract(
            cm_hash,
            "deploy",
            &[nef_bytes.clone(), manifest_payload.clone(), Vec::new()],
        )
        .expect("deploy succeeds");

    let contract = contract_from_bytes(&contract_bytes);
    assert_eq!(
        contract.hash.to_hex_string(),
        "0x7b37d4bd3d87f53825c3554bd1a617318235a685"
    );
    let deployed = engine
        .call_native_contract(cm_hash, "getContract", &[expected_hash.to_bytes()])
        .expect("read deployed contract after cached absence");
    assert_eq!(contract_from_bytes(&deployed).hash, expected_hash);

    let err = engine
        .call_native_contract(
            cm_hash,
            "deploy",
            &[nef_bytes, manifest_payload, Vec::new()],
        )
        .expect_err("duplicate deploy should fail");
    assert_native_contract_error_contains(err, "Contract already exists");
}

#[test]
fn deploy_accepts_manifest_with_empty_permissions() {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let cm_hash = ContractManagement::new().hash();
    let nef = make_nef(vec![OpCode::RET.byte(); u8::MAX as usize]);
    let nef_bytes = nef.to_bytes();
    let mut manifest = default_manifest();
    manifest.permissions.clear();
    let manifest_payload = manifest_bytes(&manifest);

    let mut engine = make_engine(snapshot, Some(UInt160::zero()), 50_000_000_000);
    let contract_bytes = engine
        .call_native_contract(
            cm_hash,
            "deploy",
            &[nef_bytes, manifest_payload, Vec::new()],
        )
        .expect("deploy with empty permissions succeeds");

    let contract = contract_from_bytes(&contract_bytes);
    assert_eq!(contract.manifest.permissions.len(), 0);
}

#[test]
fn deploy_reads_next_contract_id_from_variable_length_storage_integer() {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let cm = ContractManagement::new();
    let cm_hash = cm.hash();

    // Mirror C# StorageItem(BigInteger) encoding: compact little-endian integers.
    snapshot.add(
        StorageKey::new(
            ContractManagement::ID,
            ContractManagement::minimum_deployment_fee_key(),
        ),
        StorageItem::from_bytes(vec![0x00]),
    );
    snapshot.add(
        StorageKey::new(
            ContractManagement::ID,
            ContractManagement::contract_count_key(),
        ),
        StorageItem::from_bytes(vec![0x1f]), // 31
    );
    snapshot.add(
        StorageKey::new(ContractManagement::ID, ContractManagement::next_id_key()),
        StorageItem::from_bytes(vec![0x20]), // 32
    );

    let nef = make_nef(vec![OpCode::RET.byte(); u8::MAX as usize]);
    let manifest = default_manifest();
    let manifest_payload = manifest_bytes(&manifest);

    let mut engine = make_engine(snapshot, Some(UInt160::zero()), 50_000_000_000);
    let contract_bytes = engine
        .call_native_contract(
            cm_hash,
            "deploy",
            &[nef.to_bytes(), manifest_payload, Vec::new()],
        )
        .expect("deploy succeeds");

    let contract = contract_from_bytes(&contract_bytes);
    assert_eq!(contract.id, 32);
}

#[test]
fn deploy_increments_contract_id_after_store_roundtrip() {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let mut cache = StoreCache::new_from_store(Arc::clone(&store), false);
    let snapshot = Arc::new(cache.data_cache().clone());
    let cm_hash = ContractManagement::new().hash();
    let nef = make_nef(vec![OpCode::RET.byte()]);
    let manifest = default_manifest();
    let manifest_payload = manifest_bytes(&manifest);

    let mut first = make_engine(
        Arc::clone(&snapshot),
        Some(UInt160::parse("0x0101010101010101010101010101010101010101").unwrap()),
        50_000_000_000,
    );
    let first_bytes = first
        .call_native_contract(
            cm_hash,
            "deploy",
            &[nef.to_bytes(), manifest_payload.clone(), Vec::new()],
        )
        .expect("first deploy");
    let first_contract = contract_from_bytes(&first_bytes);
    assert_eq!(first_contract.id, 1);

    cache.commit();

    let cache_after_restart = StoreCache::new_from_store(store, false);
    let snapshot_after_restart = Arc::new(cache_after_restart.data_cache().clone());
    let mut second = make_engine(
        Arc::clone(&snapshot_after_restart),
        Some(UInt160::parse("0x0202020202020202020202020202020202020202").unwrap()),
        50_000_000_000,
    );
    let second_bytes = second
        .call_native_contract(
            cm_hash,
            "deploy",
            &[nef.to_bytes(), manifest_payload, Vec::new()],
        )
        .expect("second deploy");
    let second_contract = contract_from_bytes(&second_bytes);
    assert_eq!(second_contract.id, 2);
}

#[test]
fn update_preserves_storage_and_increments_counter() {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let cm_hash = ContractManagement::new().hash();

    let initial_nef = make_nef(vec![OpCode::RET.byte()]);
    let manifest = default_manifest();
    let manifest_payload = manifest_bytes(&manifest);

    let mut deploy_engine =
        make_engine(Arc::clone(&snapshot), Some(UInt160::zero()), 50_000_000_000);
    let contract_bytes = deploy_engine
        .call_native_contract(
            cm_hash,
            "deploy",
            &[initial_nef.to_bytes(), manifest_payload, Vec::new()],
        )
        .expect("deploy succeeds");
    let contract = contract_from_bytes(&contract_bytes);

    let storage_key = StorageKey::new(contract.id, vec![0x01]);
    snapshot.add(storage_key, StorageItem::from_bytes(vec![0x01]));

    let mut updated_manifest = default_manifest();
    updated_manifest.name = contract.manifest.name.clone();
    // P-256 fixtures built straight from neo-cryptography so this test needs no
    // neo-wallets dev-dependency (cycle breaker); mirrors what KeyPair did.
    let private_key = [1u8; 32];
    let signature = ECDsa::sign(
        &contract.hash.to_bytes(),
        &private_key,
        ECCurve::secp256r1(),
    )
    .expect("signature")
    .to_vec();
    let point =
        ECC::generate_public_key(&private_key, ECCurve::secp256r1()).expect("public key point");
    let compressed = ECC::compress_public_key(&point).expect("compressed public key");
    let pub_key =
        ECPoint::decode_compressed_with_curve(ECCurve::secp256r1(), &compressed).expect("pubkey");
    updated_manifest.groups = vec![ContractGroup::new(pub_key, signature)];

    let updated_nef = make_nef(vec![OpCode::NOP.byte(), OpCode::RET.byte()]);
    let update_payload = vec![
        updated_nef.to_bytes(),
        manifest_bytes(&updated_manifest),
        Vec::new(),
    ];

    let mut update_engine = make_engine(Arc::clone(&snapshot), None, 50_000_000_000);
    update_engine
        .load_script(
            vec![OpCode::RET.byte()],
            CallFlags::ALL,
            Some(contract.hash),
        )
        .expect("load script");
    let state = update_engine
        .current_execution_state()
        .expect("execution state");
    {
        let mut state = state.lock();
        state.call_flags = CallFlags::ALL;
        state.native_calling_script_hash = Some(contract.hash);
    }
    update_engine
        .refresh_context_tracking()
        .expect("refresh context");
    let before_update = update_engine
        .call_native_contract(cm_hash, "getContract", &[contract.hash.to_bytes()])
        .expect("prime getContract cache");
    assert_eq!(contract_from_bytes(&before_update).update_counter, 0);

    update_engine
        .call_native_contract(cm_hash, "update", &update_payload)
        .expect("update succeeds");

    let update_snapshot = update_engine.snapshot_cache();
    let updated =
        ContractManagement::get_contract_from_snapshot(update_snapshot.as_ref(), &contract.hash)
            .expect("get contract")
            .expect("contract exists");
    assert_eq!(updated.update_counter, 1);
    let after_update = update_engine
        .call_native_contract(cm_hash, "getContract", &[contract.hash.to_bytes()])
        .expect("getContract after update");
    assert_eq!(contract_from_bytes(&after_update).update_counter, 1);
    assert_eq!(updated.id, contract.id);
    assert_eq!(updated.nef.script, updated_nef.script);
    assert_eq!(updated.manifest, updated_manifest);

    let prefix = StorageKey::new(contract.id, Vec::new());
    let count = update_snapshot
        .find(Some(&prefix), SeekDirection::Forward)
        .count();
    assert_eq!(count, 1);
}

#[test]
fn update_requires_calling_context() {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let cm_hash = ContractManagement::new().hash();
    let nef = make_nef(vec![OpCode::RET.byte()]);
    let method = ContractMethodDescriptor::new(
        "testMethod".to_string(),
        Vec::new(),
        ContractParameterType::Void,
        0,
        false,
    )
    .expect("method descriptor");
    let mut manifest = ContractManifest::new("DestroyTarget".to_string());
    manifest.abi = ContractAbi::new(vec![method], Vec::new());
    let manifest_payload = manifest_bytes(&manifest);

    let mut engine = make_engine(snapshot, None, 50_000_000_000);
    let err = engine
        .call_native_contract(
            cm_hash,
            "update",
            &[nef.to_bytes(), manifest_payload, Vec::new()],
        )
        .expect_err("missing calling context should fail");
    assert_native_contract_error_contains(err, "No calling context");
}

#[test]
fn update_rejects_empty_payloads() {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let cm_hash = ContractManagement::new().hash();
    let nef = make_nef(vec![OpCode::RET.byte()]);
    let manifest = default_manifest();

    let mut deploy_engine =
        make_engine(Arc::clone(&snapshot), Some(UInt160::zero()), 50_000_000_000);
    let contract_bytes = deploy_engine
        .call_native_contract(
            cm_hash,
            "deploy",
            &[nef.to_bytes(), manifest_bytes(&manifest), Vec::new()],
        )
        .expect("deploy succeeds");
    let contract = contract_from_bytes(&contract_bytes);

    let mut update_engine = make_engine(Arc::clone(&snapshot), None, 50_000_000_000);
    update_engine
        .load_script(
            vec![OpCode::RET.byte()],
            CallFlags::ALL,
            Some(contract.hash),
        )
        .expect("load script");
    let state = update_engine
        .current_execution_state()
        .expect("execution state");
    {
        let mut state = state.lock();
        state.native_calling_script_hash = Some(contract.hash);
    }
    update_engine
        .refresh_context_tracking()
        .expect("refresh context");

    let err = update_engine
        .call_native_contract(cm_hash, "update", &[Vec::new(), Vec::new(), Vec::new()])
        .expect_err("empty payloads should fail");
    assert_native_contract_error_contains(err, "NEF file and manifest cannot both be empty");
}

#[test]
fn update_rejects_oversized_manifest() {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let cm_hash = ContractManagement::new().hash();
    let nef = make_nef(vec![OpCode::RET.byte()]);
    let manifest = default_manifest();

    let mut deploy_engine =
        make_engine(Arc::clone(&snapshot), Some(UInt160::zero()), 50_000_000_000);
    let contract_bytes = deploy_engine
        .call_native_contract(
            cm_hash,
            "deploy",
            &[nef.to_bytes(), manifest_bytes(&manifest), Vec::new()],
        )
        .expect("deploy succeeds");
    let contract = contract_from_bytes(&contract_bytes);

    let mut update_engine = make_engine(Arc::clone(&snapshot), None, 50_000_000_000);
    update_engine
        .load_script(
            vec![OpCode::RET.byte()],
            CallFlags::ALL,
            Some(contract.hash),
        )
        .expect("load script");
    let state = update_engine
        .current_execution_state()
        .expect("execution state");
    {
        let mut state = state.lock();
        state.native_calling_script_hash = Some(contract.hash);
    }
    update_engine
        .refresh_context_tracking()
        .expect("refresh context");

    let oversized_manifest = vec![0u8; MAX_MANIFEST_LENGTH + 1];
    let err = update_engine
        .call_native_contract(
            cm_hash,
            "update",
            &[Vec::new(), oversized_manifest, Vec::new()],
        )
        .expect_err("oversized manifest should fail");
    assert_native_contract_error_contains(err, "Manifest exceeds maximum allowed length");
}

#[test]
fn is_contract_and_list_contracts_filter_native() {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let cm = ContractManagement::new();
    let manifest = default_manifest();
    let nef = make_nef(vec![OpCode::RET.byte()]);
    let contract = ContractState::new(1, UInt160::zero(), nef, manifest);
    add_contract_to_snapshot(snapshot.as_ref(), &contract);

    let missing = UInt160::from_bytes(&[0x01; 20]).expect("hash");
    assert!(!ContractManagement::is_contract(snapshot.as_ref(), &missing).unwrap());
    assert!(ContractManagement::is_contract(snapshot.as_ref(), &contract.hash).unwrap());

    if let Some(native_state) = cm.contract_state(&Default::default(), 0) {
        add_contract_to_snapshot(snapshot.as_ref(), &native_state);
    }

    let list = ContractManagement::list_contracts(snapshot.as_ref()).expect("list contracts");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].hash, contract.hash);
}

#[test]
fn list_contracts_rejects_malformed_contract_payload() {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let hash = UInt160::from_bytes(&[0x11; 20]).expect("hash");
    let key = StorageKey::new(
        ContractManagement::ID,
        ContractManagement::contract_storage_key(&hash),
    );
    snapshot.add(key, StorageItem::from_bytes(vec![0xff, 0x00, 0x01]));

    let err = ContractManagement::list_contracts(snapshot.as_ref())
        .expect_err("malformed contract payload should fail");
    assert!(matches!(err, Error::Codec { .. }));
}

#[test]
fn validate_snapshot_integrity_rejects_duplicate_non_native_ids() {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let manifest = default_manifest();
    let nef = make_nef(vec![OpCode::RET.byte()]);

    let contract_a = ContractState::new(
        1,
        UInt160::from_bytes(&[0x21; 20]).expect("hash a"),
        nef.clone(),
        manifest.clone(),
    );
    let contract_b = ContractState::new(
        1,
        UInt160::from_bytes(&[0x22; 20]).expect("hash b"),
        nef,
        manifest,
    );
    add_contract_to_snapshot(snapshot.as_ref(), &contract_a);
    add_contract_to_snapshot(snapshot.as_ref(), &contract_b);

    let err = ContractManagement::validate_snapshot_integrity(snapshot.as_ref())
        .expect_err("duplicate contract ids should fail integrity check");
    assert!(matches!(err, Error::Invalid { .. }));
    assert!(
        err.to_string()
            .contains("duplicate non-native contract id 1")
    );
}

#[test]
fn hydrate_from_engine_rejects_duplicate_non_native_ids() {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let manifest = default_manifest();
    let nef = make_nef(vec![OpCode::RET.byte()]);
    let cm = ContractManagement::new();

    let contract_a = ContractState::new(
        1,
        UInt160::from_bytes(&[0x31; 20]).expect("hash a"),
        nef.clone(),
        manifest.clone(),
    );
    let contract_b = ContractState::new(
        1,
        UInt160::from_bytes(&[0x32; 20]).expect("hash b"),
        nef,
        manifest,
    );
    add_contract_to_snapshot(snapshot.as_ref(), &contract_a);
    add_contract_to_snapshot(snapshot.as_ref(), &contract_b);

    let engine = make_engine(snapshot, None, 50_000_000_000);
    let err = cm
        .hydrate_from_engine(&engine)
        .expect_err("duplicate contract ids should fail hydration");
    assert!(matches!(err, Error::Invalid { .. }));
}

#[test]
fn has_method_accepts_any_parameter_count() {
    let cm = ContractManagement::new();
    let mut manifest = default_manifest();
    manifest.abi = ContractAbi::new(
        vec![
            ContractMethodDescriptor::new(
                "alpha".to_string(),
                vec![
                    ContractParameterDefinition::new("p0".to_string(), ContractParameterType::Any)
                        .unwrap(),
                ],
                ContractParameterType::Void,
                0,
                true,
            )
            .unwrap(),
        ],
        Vec::new(),
    );

    let nef = make_nef(vec![OpCode::RET.byte()]);
    let contract = ContractState::new(7, UInt160::zero(), nef, manifest);
    {
        let mut storage = cm.storage.write();
        storage.contracts.insert(contract.hash, contract.clone());
        storage.contract_ids.insert(contract.id, contract.hash);
    }

    assert!(cm.has_method(&contract.hash, "alpha", 1).unwrap());
    assert!(cm.has_method(&contract.hash, "alpha", -1).unwrap());
    assert!(!cm.has_method(&contract.hash, "alpha", 2).unwrap());
}

#[test]
fn contract_hashes_sorted_and_non_native() {
    let cm = ContractManagement::new();
    let manifest = default_manifest();
    let nef = make_nef(vec![OpCode::RET.byte()]);

    let contract_a = ContractState::new(
        2,
        UInt160::from_bytes(&[0x02; 20]).unwrap(),
        nef.clone(),
        manifest.clone(),
    );
    let contract_b = ContractState::new(
        1,
        UInt160::from_bytes(&[0x01; 20]).unwrap(),
        nef.clone(),
        manifest,
    );
    let native = ContractState::new(
        -5,
        UInt160::from_bytes(&[0xFF; 20]).unwrap(),
        nef,
        default_manifest(),
    );

    {
        let mut storage = cm.storage.write();
        storage
            .contracts
            .insert(contract_a.hash, contract_a.clone());
        storage
            .contracts
            .insert(contract_b.hash, contract_b.clone());
        storage.contracts.insert(native.hash, native.clone());
        storage.contract_ids.insert(contract_a.id, contract_a.hash);
        storage.contract_ids.insert(contract_b.id, contract_b.hash);
        storage.contract_ids.insert(native.id, native.hash);
    }

    let hashes = cm.get_contract_hashes().expect("hashes");
    assert_eq!(hashes, vec![contract_b.hash, contract_a.hash]);
}

#[test]
fn get_contract_hashes_returns_iterator() {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let cm_hash = ContractManagement::new().hash();
    let manifest = default_manifest();
    let nef = make_nef(vec![OpCode::RET.byte()]);

    let contract_a = ContractState::new(
        1,
        UInt160::from_bytes(&[0x01; 20]).unwrap(),
        nef.clone(),
        manifest.clone(),
    );
    let contract_b = ContractState::new(
        2,
        UInt160::from_bytes(&[0x02; 20]).unwrap(),
        nef.clone(),
        manifest,
    );
    add_contract_to_snapshot(snapshot.as_ref(), &contract_a);
    add_contract_to_snapshot(snapshot.as_ref(), &contract_b);

    let mut engine = make_engine(snapshot, None, 50_000_000_000);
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

    assert_eq!(hashes, vec![contract_a.hash, contract_b.hash]);
}

#[test]
fn destroy_removes_contract_and_storage() {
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

    let storage_key = StorageKey::new(contract.id, vec![0x01]);
    snapshot.add(storage_key, StorageItem::from_bytes(vec![0x01]));
    let cached = engine
        .call_native_contract(cm_hash, "getContract", &[contract.hash.to_bytes()])
        .expect("prime contract caches before destroy");
    assert!(!cached.is_empty());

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

    let engine_snapshot = engine.snapshot_cache();
    let prefix = StorageKey::new(contract.id, Vec::new());
    assert!(
        engine_snapshot
            .find(Some(&prefix), SeekDirection::Forward)
            .next()
            .is_none()
    );

    let contract_key = StorageKey::new(
        ContractManagement::ID,
        ContractManagement::contract_storage_key(&contract.hash),
    );
    assert!(engine_snapshot.get(&contract_key).is_none());
    let destroyed = engine
        .call_native_contract(cm_hash, "getContract", &[contract.hash.to_bytes()])
        .expect("read destroyed contract after cached hit");
    assert!(destroyed.is_empty());
}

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
    let mut contract = ContractState::default();
    contract.id = 7;
    contract.hash = UInt160::from_bytes(&[0x11; 20]).expect("hash");
    contract.nef = make_nef(vec![OpCode::RET.byte()]);
    contract.manifest = default_manifest();
    contract.update_counter = 0;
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
}
