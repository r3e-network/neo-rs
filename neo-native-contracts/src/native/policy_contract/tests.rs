#![allow(dead_code, unused_imports)]

//!
//! tests.rs - Tests for PolicyContract
//!
//! Migrated from `neo-core/src/smart_contract/native/policy_contract/tests.rs`.
//! Test names preserved verbatim.
//!
//! Import adaptation:
//! - `crate::hardfork::HardforkManager` → `neo_protocol::HardforkManager`
//! - `crate::ledger::{Block, BlockHeader, create_genesis_block}` → `neo_protocol::execution::{Block, BlockHeader}` + `crate::genesis::create_genesis_block`
//! - `crate::neo_vm::StackItem` → `neo_vm::StackItem`
//! - `crate::network::p2p::payloads::{...}` → `neo_protocol::payloads::{...}`
//! - `crate::persistence::PersistenceDataCache` → `neo_storage::persistence::PersistenceDataCache`
//! - `crate::protocol_settings::ProtocolSettings` → `neo_protocol::ProtocolSettings`
//! - `crate::script_builder::ScriptBuilder` → `neo_vm::ScriptBuilder`
//! - `crate::smart_contract::application_engine::ApplicationEngine` → `neo_smart_contract::application_engine::ApplicationEngine`
//! - `crate::smart_contract::binary_serializer::BinarySerializer` → `neo_vm::BinarySerializer`
//! - `crate::smart_contract::call_flags::CallFlags` → `neo_primitives::CallFlags`
//! - `crate::smart_contract::contract::Contract` → `neo_smart_contract::contract::Contract`
//! - `crate::smart_contract::iterators::IteratorInterop` → `neo_smart_contract::iterators::IteratorInterop`
//! - `crate::smart_contract::iterators::iterator::StorageIterator` → `neo_smart_contract::iterators::StorageIterator`
//! - `crate::smart_contract::native::{...}` → `crate::native::{...}`
//! - `crate::smart_contract::storage_key::StorageKey` → `neo_storage::StorageKey`
//! - `crate::smart_contract::trigger_type::TriggerType` → `neo_primitives::trigger_type::TriggerType`
//! - `crate::{UInt160, UInt256, Verifiable}` → `neo_primitives::{UInt160, UInt256, Verifiable}`
//! - `crate::error::CoreResult` → `neo_smart_contract::error::CoreResult`
//! - `crate::smart_contract::application_engine::FEE_FACTOR` → `neo_smart_contract::application_engine::FEE_FACTOR`
//! - `crate::smart_contract::native::fungible_token::PREFIX_ACCOUNT` → `crate::native::fungible_token::PREFIX_ACCOUNT`
//! - `crate::persistence::StorageItem` → `neo_storage::StorageItem`
//!
//! NOTE (handoff): `hex::decode` is used below but `hex` is not yet a
//! dev-dependency of neo-native-contracts. Task-89 owns Cargo.toml.
//!
//! Task-191: `create_genesis_block` now lives in this crate (`crate::genesis`) and
//! returns `neo_protocol::payloads::Block` directly, so the former field-by-field
//! transcription out of neo-core's ledger `Block` is gone and the
//! `neo-native-contracts` → `neo-core` dev-edge is retired.

use super::*;
use crate::genesis::create_genesis_block;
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
use neo_protocol::execution::conversions::convert_ledger_block;
use neo_protocol::execution::{Block, BlockHeader};
use neo_protocol::payloads::{Signer, Transaction, Witness, WitnessScope};
use neo_smart_contract::application_engine::ApplicationEngine;
use neo_smart_contract::contract::Contract;
use neo_smart_contract::iterators::IteratorInterop;
use neo_smart_contract::iterators::iterator::StorageIterator;
use neo_storage::StorageKey;
use neo_storage::persistence::PersistenceDataCache;
use neo_vm::BinarySerializer;
use neo_vm::ScriptBuilder;
use neo_vm::StackItem;
use neo_vm::{ExecutionEngineLimits, OpCode, StackValue, VmState as VMState};
use num_bigint::BigInt;
use num_traits::{ToPrimitive, Zero};
use std::sync::Arc;

macro_rules! policy_scalar_setter_test {
    (
        fn $name:ident;
        setter: $setter:literal,
        valid: [$($valid_arg:expr),* $(,)?],
        getter: $getter:literal,
        getter_args: [$($getter_arg:expr),* $(,)?],
        default: $default:expr,
        expected: $expected:expr
        $(, invalid: [$( [$($invalid_arg:expr),* $(,)?] ),* $(,)?])?
        $(,)?
    ) => {
        #[test]
        fn $name() {
            let harness = PolicyTestHarness::new();
            let valid_args = vec![$($valid_arg),*];
            let getter_args = vec![$($getter_arg),*];

            let mut engine = harness.unsigned_engine();
            let result = harness.call_policy(&mut engine, $setter, &valid_args);
            assert!(result.is_err());
            assert_eq!(harness.get_i64(&mut engine, $getter, &getter_args), $default);

            let mut engine = harness.committee_engine();
            $(
                $(
                    let invalid_args = vec![$($invalid_arg),*];
                    let result = harness.call_policy(&mut engine, $setter, &invalid_args);
                    assert!(result.is_err());
                    assert_eq!(harness.get_i64(&mut engine, $getter, &getter_args), $default);
                )*
            )?

            let ret = harness
                .call_policy(&mut engine, $setter, &valid_args)
                .expect($setter);
            assert!(ret.is_empty());
            assert_eq!(harness.get_i64(&mut engine, $getter, &getter_args), $expected);
        }
    };
}

mod part_1;
mod part_2;

pub(super) const TEST_GAS_LIMIT: i64 = 5_000_000_000;

pub(super) fn settings_all_active() -> ProtocolSettings {
    // MainNet base supplies the standby committee required by committee-only
    // methods; every hardfork is force-enabled for the tested code paths.
    let mut settings = ProtocolSettings::mainnet();
    let mut hardforks = std::collections::HashMap::new();
    for &hardfork in HardforkManager::all() {
        hardforks.insert(hardfork, 0);
    }
    settings.hardforks = hardforks;
    settings
}

pub(super) fn make_snapshot_with_genesis(settings: &ProtocolSettings) -> Arc<PersistenceDataCache> {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let genesis = create_genesis_block(settings);

    let mut on_persist = ApplicationEngine::new(
        TriggerType::OnPersist,
        None,
        Arc::clone(&snapshot),
        Some(genesis.clone()),
        settings.clone(),
        TEST_GAS_LIMIT,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("on persist engine");
    on_persist.native_on_persist().expect("native on persist");

    let mut post_persist = ApplicationEngine::new(
        TriggerType::PostPersist,
        None,
        Arc::clone(&snapshot),
        Some(genesis),
        settings.clone(),
        TEST_GAS_LIMIT,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("post persist engine");
    post_persist
        .native_post_persist()
        .expect("native post persist");

    snapshot
}

pub(super) fn make_block(index: u32, timestamp: u64) -> Block {
    let header = BlockHeader::new(
        0,
        UInt256::zero(),
        UInt256::zero(),
        timestamp,
        0,
        index,
        0,
        UInt160::zero(),
        vec![Witness::empty()],
    );
    Block::new(header, Vec::new())
}

pub(super) fn make_engine(
    snapshot: Arc<PersistenceDataCache>,
    settings: ProtocolSettings,
    signers: Vec<Signer>,
    persisting_block: Option<Block>,
) -> ApplicationEngine {
    let container = if signers.is_empty() {
        None
    } else {
        let mut tx = Transaction::new();
        tx.set_signers(signers);
        tx.set_witnesses(vec![Witness::empty(); tx.signers().len()]);
        tx.set_script(vec![OpCode::NOP.byte()]);
        Some(Arc::new(tx) as Arc<dyn Verifiable>)
    };

    ApplicationEngine::new(
        TriggerType::Application,
        container,
        snapshot,
        persisting_block.map(convert_ledger_block),
        settings,
        TEST_GAS_LIMIT,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("engine")
}

pub(super) fn make_engine_with_script(
    snapshot: Arc<PersistenceDataCache>,
    settings: ProtocolSettings,
    signers: Vec<Signer>,
    persisting_block: Option<Block>,
    script: Vec<u8>,
) -> ApplicationEngine {
    let mut tx = Transaction::new();
    tx.set_signers(signers);
    tx.set_witnesses(vec![Witness::empty(); tx.signers().len()]);
    tx.set_script(script.clone());

    let container: Arc<dyn Verifiable> = Arc::new(tx);
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(container),
        snapshot,
        persisting_block.map(convert_ledger_block),
        settings,
        TEST_GAS_LIMIT,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("engine");

    engine
        .load_script(script, CallFlags::ALL, None)
        .expect("load script");
    engine
}

pub(super) fn committee_address(
    settings: &ProtocolSettings,
    snapshot: &PersistenceDataCache,
) -> UInt160 {
    NativeHelpers::committee_address(settings, Some(snapshot))
}

pub(super) struct PolicyTestHarness {
    pub(super) settings: ProtocolSettings,
    pub(super) snapshot: Arc<PersistenceDataCache>,
    pub(super) block: Block,
    pub(super) policy: PolicyContract,
}

impl PolicyTestHarness {
    pub(super) fn new() -> Self {
        let settings = settings_all_active();
        let snapshot = make_snapshot_with_genesis(&settings);
        let block = make_block(1000, 1_000);
        let policy = PolicyContract::new();
        Self {
            settings,
            snapshot,
            block,
            policy,
        }
    }

    pub(super) fn unsigned_engine(&self) -> ApplicationEngine {
        make_engine(
            Arc::clone(&self.snapshot),
            self.settings.clone(),
            Vec::new(),
            Some(self.block.clone()),
        )
    }

    pub(super) fn committee_engine(&self) -> ApplicationEngine {
        make_engine(
            Arc::clone(&self.snapshot),
            self.settings.clone(),
            vec![Signer::new(
                committee_address(&self.settings, self.snapshot.as_ref()),
                WitnessScope::GLOBAL,
            )],
            Some(self.block.clone()),
        )
    }

    pub(super) fn committee_engine_without_block(&self) -> ApplicationEngine {
        self.signer_engine_without_block(committee_address(&self.settings, self.snapshot.as_ref()))
    }

    pub(super) fn signer_engine_without_block(&self, signer: UInt160) -> ApplicationEngine {
        make_engine(
            Arc::clone(&self.snapshot),
            self.settings.clone(),
            vec![Signer::new(signer, WitnessScope::GLOBAL)],
            None,
        )
    }

    pub(super) fn call_policy(
        &self,
        engine: &mut ApplicationEngine,
        method: &str,
        args: &[Vec<u8>],
    ) -> neo_smart_contract::error::CoreResult<Vec<u8>> {
        engine.call_native_contract(self.policy.hash(), method, args)
    }

    pub(super) fn get_i64(
        &self,
        engine: &mut ApplicationEngine,
        method: &str,
        args: &[Vec<u8>],
    ) -> i64 {
        let ret = self.call_policy(engine, method, args).expect(method);
        bytes_to_i64(&ret)
    }
}

pub(super) fn almost_full_committee_address(
    settings: &ProtocolSettings,
    snapshot: &PersistenceDataCache,
) -> UInt160 {
    let committee = NeoToken::new()
        .committee_from_snapshot(snapshot)
        .filter(|members| !members.is_empty())
        .unwrap_or_else(|| settings.standby_committee.clone());
    let len = committee.len();
    let min = std::cmp::max(1, len.saturating_sub((len.saturating_sub(1)) / 2));
    let m = std::cmp::max(min, len.saturating_sub(2));
    Contract::create_multi_sig_contract(m, &committee).script_hash()
}

pub(super) fn int_arg_i64(value: i64) -> Vec<u8> {
    StackItem::from_int(value)
        .as_bytes()
        .expect("integer bytes")
}

pub(super) fn int_arg_u32(value: u32) -> Vec<u8> {
    StackItem::from_int(value as i64)
        .as_bytes()
        .expect("integer bytes")
}

pub(super) fn int_arg_u8(value: u8) -> Vec<u8> {
    StackItem::from_int(value as i64)
        .as_bytes()
        .expect("integer bytes")
}

pub(super) fn bytes_to_i64(bytes: &[u8]) -> i64 {
    StackItem::from_byte_string(bytes.to_vec())
        .as_int()
        .expect("int")
        .to_i64()
        .expect("i64")
}

pub(super) fn bytes_to_bool(bytes: &[u8]) -> bool {
    StackItem::from_byte_string(bytes.to_vec())
        .as_bool()
        .expect("bool")
}

pub(super) fn emit_dynamic_call(
    builder: &mut ScriptBuilder,
    contract_hash: &UInt160,
    method: &str,
    args: &[Vec<u8>],
) {
    for arg in args {
        builder.emit_push_byte_array(arg);
    }
    builder.emit_push_int(args.len() as i64);
    builder.emit_opcode(OpCode::PACK);
    builder.emit_push_int(CallFlags::ALL.bits() as i64);
    builder.emit_push_string(method);
    builder.emit_push_byte_array(&contract_hash.to_bytes());
    builder
        .emit_syscall("System.Contract.Call")
        .expect("System.Contract.Call syscall");
}
