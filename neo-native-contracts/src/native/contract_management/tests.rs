#![allow(dead_code, unused_imports)]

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
use neo_codec::BinaryWriter;
use neo_cryptography::{ECC, ECCurve, ECDsa, ECPoint};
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

mod part_1;
mod part_2;
mod pointer_parity;

pub(super) fn default_manifest() -> ContractManifest {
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

pub(super) fn manifest_bytes(manifest: &ContractManifest) -> Vec<u8> {
    let json = manifest.to_json().expect("manifest json");
    serde_json::to_vec(&json).expect("manifest json bytes")
}

pub(super) fn make_nef(script: Vec<u8>) -> NefFile {
    NefFile::new(String::new(), script)
}

pub(super) fn contract_from_bytes(bytes: &[u8]) -> ContractState {
    let value =
        BinarySerializer::deserialize_stack_value(bytes).expect("deserialize contract state value");
    let mut contract = ContractState::default();
    contract
        .from_stack_value(value)
        .expect("parse contract state value");
    contract
}

pub(super) fn assert_native_contract_error_contains(err: Error, expected: &str) {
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

pub(super) fn add_contract_to_snapshot(snapshot: &PersistenceDataCache, contract: &ContractState) {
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

pub(super) fn make_engine(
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
